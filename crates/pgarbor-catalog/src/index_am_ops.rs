//! Operator family, strategy, returnability, and comparison helpers for index access methods.

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::{TypeEnv, TypeId};

use super::{builtin_opclass, default_opclass, key_rule, method_of, support_proc, KeyRule};
use crate::builtin;
use crate::env::CatalogEnv;
use crate::model::IndexMethod;

/// Strategy of `operator` in the operator family of `opclass` for a search (`amoppurpose = 's'`).
pub fn search_strategy(env: &CatalogEnv, opclass: Oid, operator: Oid) -> Option<i16> {
    let family = opclass_family(env, opclass)?;
    if let Some(f) = env.snapshot().user_opfamily(family) {
        return f.operators.iter().find(|o| o.operator == operator && o.purpose == b's').map(|o| o.strategy);
    }
    builtin::ext_rows::AMOPS.iter().find(|r| r.1 == family && r.6 == operator && r.5 == b's').map(|r| r.4)
}

/// Strategy of `operator` in the operator family of `opclass` for `ORDER BY key OP value` (`amoppurpose = 'o'`).
pub fn distance_strategy(env: &CatalogEnv, opclass: Oid, operator: Oid) -> Option<i16> {
    let family = opclass_family(env, opclass)?;
    env.family_operators(family).iter().find(|o| o.operator == operator && o.purpose == b'o').map(|o| o.strategy)
}

const GIST_COMPRESS: i16 = 3;
const GIST_FETCH: i16 = 9;
const SPGIST_CONFIG: i16 = 1;

/// Whether an index of `method` has the values of the column at `position` (from 1) in its entries (`amcanreturn`).
/// `opclass` is `None` for an INCLUDE column. The answer is `None` for such a column of a GiST index, whose method
/// does not know it.
pub fn returnable(env: &CatalogEnv, method: IndexMethod, position: usize, opclass: Option<Oid>) -> Option<bool> {
    match method {
        IndexMethod::Btree => Some(true),
        IndexMethod::Gist => opclass.map(|class| {
            support_proc(env, class, GIST_FETCH).is_some() || support_proc(env, class, GIST_COMPRESS).is_none()
        }),
        // PG `spgcanreturn`: INCLUDE columns always, the key when its leaf values are not lossy.
        IndexMethod::SpGist => Some(match opclass.filter(|_| position == 1) {
            Some(class) => support_proc(env, class, SPGIST_CONFIG)
                .and_then(|config| env.internal_symbol(config))
                .is_some_and(|config| config != "spg_bbox_quad_config"),
            None => true,
        }),
        IndexMethod::Hash | IndexMethod::Gin | IndexMethod::Brin => Some(false),
    }
}

/// Strategy of the built-in operator `op` in the built-in btree operator families.
pub fn btree_strategy(op: Oid) -> Option<i16> {
    let btree = IndexMethod::Btree.am_oid();
    builtin::ext_rows::AMOPS.iter().find(|r| r.7 == btree && r.6 == op && r.5 == b's').map(|r| r.4)
}

/// The built-in btree operator families that hold `op` as a search operator, each with its strategy there.
pub fn btree_interpretations(op: Oid) -> impl Iterator<Item = (Oid, i16)> {
    let btree = IndexMethod::Btree.am_oid();
    builtin::ext_rows::AMOPS.iter().filter(move |r| r.7 == btree && r.6 == op && r.5 == b's').map(|r| (r.1, r.4))
}

/// The member of `strategy` that stands beside the built-in btree operator `op`: same family, same
/// operand types (PG `get_opfamily_member`).
pub fn btree_sibling(op: Oid, strategy: i16) -> Option<Oid> {
    let btree = IndexMethod::Btree.am_oid();
    let member = builtin::ext_rows::AMOPS.iter().find(|r| r.7 == btree && r.6 == op && r.5 == b's')?;
    builtin::ext_rows::AMOPS
        .iter()
        .find(|r| r.7 == btree && r.5 == b's' && (r.1, r.2, r.3) == (member.1, member.2, member.3) && r.4 == strategy)
        .map(|r| r.6)
}

/// Whether `op` can order rows (PG `get_ordering_op_properties`): the direction it sorts in, true for
/// descending, when it is the `<` or `>` member of a btree operator family.
pub fn ordering_operator(env: &CatalogEnv, op: Oid) -> Option<bool> {
    const LESS: i16 = 1;
    const GREATER: i16 = 5;
    let btree = IndexMethod::Btree.am_oid();
    let builtin = builtin::ext_rows::AMOPS.iter().filter(|r| r.7 == btree && r.6 == op && r.5 == b's' && r.2 == r.3).map(|r| r.4);
    let families = env.snapshot().user_opfamilies().filter(|f| f.method == btree);
    let user = families.flat_map(|f| &f.operators).filter(|o| o.operator == op && o.purpose == b's' && o.lefttype == o.righttype);
    builtin.chain(user.map(|o| o.strategy)).find_map(|strategy| match strategy {
        LESS => Some(false),
        GREATER => Some(true),
        _ => None,
    })
}

/// The `<` (`>` when `descending`) that sorts `type_oid` when its default btree operator class is a user
/// class with an order of its own; `None` when the builtin order of the type applies.
pub fn user_sort_operator(env: &CatalogEnv, type_oid: Oid, descending: bool) -> Option<Oid> {
    env.snapshot().user_opclasses().next()?;
    let class = default_opclass(env, type_oid, IndexMethod::Btree)?;
    if key_rule(env, class) != Some(KeyRule::Compared) {
        return None;
    }
    strategy_operator(env, class, if descending { 5 } else { 1 })
}

/// `opcfamily` of a builtin or user operator class.
pub fn opclass_family(env: &CatalogEnv, opclass: Oid) -> Option<Oid> {
    builtin_opclass(opclass)
        .map(|c| c.family)
        .or_else(|| env.snapshot().user_opclass(opclass).map(|c| c.family))
}

/// The `=` that belongs with the user ordering operator `op`: the equality member for the same operand
/// types in a btree family that orders by `op` (PG `make_row_comparison_op`).
pub fn row_equality_operator(env: &CatalogEnv, op: Oid) -> Option<Oid> {
    const EQUAL: i16 = 3;
    env.snapshot().user_opfamilies().filter(|f| f.method == IndexMethod::Btree.am_oid()).find_map(|f| {
        let member = f.operators.iter().find(|o| o.operator == op && o.purpose == b's' && o.strategy != EQUAL)?;
        f.operators
            .iter()
            .find(|o| o.strategy == EQUAL && o.lefttype == member.lefttype && o.righttype == member.righttype)
            .map(|o| o.operator)
    })
}

/// `opcintype` of a builtin or user operator class.
pub fn opclass_input_type(env: &CatalogEnv, opclass: Oid) -> Option<Oid> {
    builtin_opclass(opclass)
        .map(|c| c.input_type)
        .or_else(|| env.snapshot().user_opclass(opclass).map(|c| c.input_type))
}

/// The type whose encoding orders and matches the keys of an index column. PostgreSQL compares by the
/// operator class, so `bpchar_ops` on a text column keys the values as bpchar does (trailing spaces
/// ignored), and `text_ops` on a bpchar column keeps them. Both types hold the same `Datum::Text`.
pub fn key_encoding_type(env: &CatalogEnv, column: TypeId, opclass: Oid) -> TypeId {
    use pgarbor_types::oids;
    let text_like = |oid: Oid| matches!(oid, oids::TEXT | oids::VARCHAR | oids::BPCHAR);
    let base = pgarbor_types::registry::base_type(env, column.oid);
    match opclass_input_type(env, opclass) {
        Some(input) if input != base && text_like(input) && text_like(base) => TypeId::of(input),
        _ => column,
    }
}

/// The operator of `strategy` over the input type of `opclass` (PG `get_opfamily_member`).
pub fn strategy_operator(env: &CatalogEnv, opclass: Oid, strategy: i16) -> Option<Oid> {
    let input = opclass_input_type(env, opclass)?;
    env.family_operators(opclass_family(env, opclass)?)
        .into_iter()
        .find(|o| o.lefttype == input && o.righttype == input && o.strategy == strategy && o.purpose == b's')
        .map(|o| o.operator)
}

/// What a temporal key asks of an operator class (PG `CompareType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compare {
    Equal,
    Overlap,
    ContainedBy,
}

/// PG `GetOperatorFromCompareType` for a GiST operator class over its input type.
pub fn compare_operator(env: &CatalogEnv, opclass: Oid, compare: Compare) -> Result<Oid> {
    // The function that translates a comparison into a strategy is registered for the type "any".
    const TRANSLATE_CMPTYPE: i16 = 12;
    const ANY: Oid = 2276;
    let (number, strategy, what) = match compare {
        Compare::Equal => (3, 18, "an equality"),
        Compare::Overlap => (7, 3, "an overlaps"),
        Compare::ContainedBy => (8, 8, "a contained-by"),
    };
    let procs = opclass_family(env, opclass).map(|f| env.family_procs(f)).unwrap_or_default();
    let translate = procs.iter().find(|p| p.lefttype == ANY && p.righttype == ANY && p.procnum == TRANSLATE_CMPTYPE);
    let translates = translate.is_some();
    // The function of `btree_gist` answers with btree strategy numbers, and only for what btree can compare.
    let of_btree = translate.is_some_and(|p| {
        env.snapshot().function(p.proc).is_some_and(|f| f.name == "gist_translate_cmptype_btree")
    });
    let strategy = match (of_btree, compare) {
        (false, _) => Some(strategy),
        (true, Compare::Equal) => Some(3),
        (true, _) => None,
    };
    let operator = strategy.filter(|_| translates).and_then(|strategy| strategy_operator(env, opclass, strategy));
    if let Some(operator) = operator {
        return Ok(operator);
    }
    let input = opclass_input_type(env, opclass).unwrap_or(0);
    let ty = env.type_info(input).map_or_else(|| input.to_string(), |t| t.name.to_string());
    let family = opclass_family(env, opclass).and_then(|f| env.opfamily_info(f)).map_or_else(|| "?".to_string(), |f| f.name);
    let detail = match translates {
        true => format!("There is no suitable operator in operator family \"{family}\" for access method \"gist\"."),
        false => format!(
            "Could not translate compare type {number} for operator family \"{family}\" of access method \"gist\"."
        ),
    };
    Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("could not identify {what} operator for type {ty}")).with_detail(detail))
}

/// The equality operator of a btree or hash operator class over its input type
/// (PG `get_opfamily_member_for_cmptype` with `COMPARE_EQ`).
pub fn equality_operator(env: &CatalogEnv, opclass: Oid) -> Option<Oid> {
    let am = match builtin_opclass(opclass) {
        Some(c) => c.method,
        None => env.snapshot().user_opclass(opclass)?.method,
    };
    let strategy = match method_of(env, am)? {
        IndexMethod::Btree => 3,
        IndexMethod::Hash => 1,
        _ => return None,
    };
    strategy_operator(env, opclass, strategy)
}
