//! Index access method property helpers extracted from `introspect.rs`.
use super::*;
use crate::index_am;
use crate::model::IndexMethod;

/// What an index access method can do (the fields of PG `IndexAmRoutine` that properties report).
#[derive(Default)]
struct AmTraits {
    order: bool,
    order_by_op: bool,
    backward: bool,
    unique: bool,
    multi_col: bool,
    search_array: bool,
    search_nulls: bool,
    clusterable: bool,
    include: bool,
    /// Has `amgettuple`: plain index scans and exclusion constraints.
    tuples: bool,
}

/// The traits of a builtin method. A user access method has those of its handler.
fn am_traits(method: IndexMethod) -> AmTraits {
    let none = AmTraits::default();
    match method {
        IndexMethod::Btree => AmTraits {
            order: true,
            order_by_op: false,
            backward: true,
            unique: true,
            multi_col: true,
            search_array: true,
            search_nulls: true,
            clusterable: true,
            include: true,
            tuples: true,
        },
        IndexMethod::Hash => AmTraits { backward: true, tuples: true, ..none },
        IndexMethod::Gist => AmTraits {
            order_by_op: true,
            multi_col: true,
            search_nulls: true,
            clusterable: true,
            include: true,
            tuples: true,
            ..none
        },
        IndexMethod::Gin => AmTraits { multi_col: true, ..none },
        IndexMethod::SpGist => AmTraits { order_by_op: true, search_nulls: true, include: true, tuples: true, ..none },
        IndexMethod::Brin => AmTraits { multi_col: true, search_nulls: true, ..none },
    }
}

fn vector_am_traits() -> AmTraits {
    AmTraits {
        order: false,
        order_by_op: true,
        backward: false,
        unique: false,
        multi_col: false,
        search_array: false,
        search_nulls: false,
        clusterable: false,
        include: false,
        tuples: true,
    }
}

/// AM-wide properties (`pg_indexam_has_property`).
fn am_property(method: IndexMethod, vector_am: Option<index_am::VectorAm>, prop: &str) -> Option<bool> {
    let am = if vector_am.is_some() { vector_am_traits() } else { am_traits(method) };
    match prop {
        "can_order" => Some(am.order),
        "can_unique" => Some(am.unique),
        "can_multi_col" => Some(am.multi_col),
        "can_exclude" => Some(am.tuples),
        "can_include" => Some(am.include),
        _ => None,
    }
}

/// Index-wide properties (`pg_index_has_property`).
fn index_wide_property(method: IndexMethod, vector_am: Option<index_am::VectorAm>, prop: &str) -> Option<bool> {
    let am = if vector_am.is_some() { vector_am_traits() } else { am_traits(method) };
    match prop {
        "clusterable" => Some(am.clusterable),
        "index_scan" => Some(am.tuples),
        "bitmap_scan" => Some(vector_am.is_none()),
        "backward_scan" => Some(am.backward),
        _ => None,
    }
}

/// One index attribute as the column properties see it.
#[derive(Clone, Copy)]
struct KeyPart {
    /// 1-based position in the index.
    position: usize,
    /// Operator class of a key column; `None` for INCLUDE columns.
    opclass: Option<Oid>,
    descending: bool,
    nulls_first: bool,
}

/// Column properties (`pg_index_column_has_property`), PG `amutils.c` with the `amproperty` and
/// `amcanreturn` functions of the methods.
fn column_property(
    env: &CatalogEnv,
    method: IndexMethod,
    vector_am: Option<index_am::VectorAm>,
    part: KeyPart,
    prop: &str,
) -> Option<bool> {
    let am = if vector_am.is_some() { vector_am_traits() } else { am_traits(method) };
    let of_key = |value: bool| part.opclass.map(|_| value);
    match prop {
        "asc" => of_key(am.order && !part.descending),
        "desc" => of_key(am.order && part.descending),
        "nulls_first" => of_key(am.order && part.nulls_first),
        "nulls_last" => of_key(am.order && !part.nulls_first),
        "orderable" => Some(am.order && part.opclass.is_some()),
        "distance_orderable" if vector_am.is_some() => part.opclass.map(|class| {
            let (Some(family), Some(input)) =
                (index_am::opclass_family(env, class), index_am::opclass_input_type(env, class))
            else {
                return false;
            };
            env.family_operators(family)
                .iter()
                .any(|o| o.purpose == b'o' && (o.lefttype == input || o.righttype == input))
        }),
        "distance_orderable" if am.order_by_op => part.opclass.map(|class| distance_orderable(env, method, class)),
        "distance_orderable" => Some(false),
        "returnable" if vector_am.is_some() => Some(false),
        "returnable" => index_am::returnable(env, method, part.position, part.opclass),
        "search_array" => of_key(am.search_array),
        "search_nulls" => of_key(am.search_nulls),
        _ => None,
    }
}

const GIST_DISTANCE: i16 = 8;

/// Whether an index column can return its rows by distance: a GiST class needs the distance function,
/// an SP-GiST family an ordering operator on the input type.
fn distance_orderable(env: &CatalogEnv, method: IndexMethod, opclass: Oid) -> bool {
    if method == IndexMethod::Gist {
        return index_am::support_proc(env, opclass, GIST_DISTANCE).is_some();
    }
    let (Some(family), Some(input)) = (index_am::opclass_family(env, opclass), index_am::opclass_input_type(env, opclass)) else {
        return false;
    };
    env.family_operators(family).iter().any(|o| o.purpose == b'o' && (o.lefttype == input || o.righttype == input))
}

/// Method behind an index OID; `None` when the OID is not an index. System indexes carry no
/// `pg_index` row here and are treated as btree.
fn index_method(ctx: &CatalogCallCtx, oid: Oid) -> Option<IndexMethod> {
    let snap = ctx.env.snapshot();
    let (_, _, kind) = snap.class_identity(oid)?;
    if !matches!(kind.as_char(), b'i' | b'I') {
        return None;
    }
    Some(snap.index(oid).map_or(IndexMethod::Btree, |idx| idx.method))
}

fn property_result(value: Option<bool>) -> Result<Datum> {
    Ok(value.map_or(Datum::Null, Datum::Bool))
}

/// Property names are matched without regard to case.
fn property_arg(args: &[Datum], i: usize) -> Option<String> {
    text_arg(args, i).map(str::to_ascii_lowercase)
}

pub(super) fn indexam_has_property(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(am), Some(prop)) = (oid_arg(args, 0), property_arg(args, 1)) else {
        return Ok(Datum::Null);
    };
    let vector_am = index_am::vector_am_of(ctx.env, am);
    property_result(index_am::method_of(ctx.env, am).and_then(|method| am_property(method, vector_am, &prop)))
}

pub(super) fn index_has_property(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(oid), Some(prop)) = (oid_arg(args, 0), property_arg(args, 1)) else {
        return Ok(Datum::Null);
    };
    let vector_am = ctx
        .env
        .snapshot()
        .index(oid)
        .and_then(|idx| index_am::vector_am_of(ctx.env, idx.user_am));
    property_result(index_method(ctx, oid).and_then(|method| index_wide_property(method, vector_am, &prop)))
}

pub(super) fn index_column_has_property(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(oid), Some(colno), Some(prop)) =
        (oid_arg(args, 0), args.get(1).and_then(Datum::as_i32), property_arg(args, 2))
    else {
        return Ok(Datum::Null);
    };
    let Some(method) = index_method(ctx, oid) else {
        return Ok(Datum::Null);
    };
    // System indexes have no `pg_index` row, so their column properties are unknown (NULL).
    let Some(idx) = ctx.env.snapshot().index(oid) else {
        return Ok(Datum::Null);
    };
    let vector_am = index_am::vector_am_of(ctx.env, idx.user_am);
    let Some((position, key)) =
        usize::try_from(colno).ok().and_then(|n| Some((n, idx.keys.get(n.checked_sub(1)?)?)))
    else {
        return Ok(Datum::Null);
    };
    let part = KeyPart {
        position,
        opclass: (position <= idx.n_key_columns as usize).then_some(key.opclass),
        descending: key.descending,
        nulls_first: key.nulls_first,
    };
    property_result(column_property(ctx.env, method, vector_am, part, &prop))
}

/// `_pg_index_position(index oid, attnum)`: 1-based position of the attnum in `indkey`, NULL if absent.
pub(super) fn index_position(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(oid), Some(attnum)) = (oid_arg(args, 0), args.get(1).and_then(Datum::as_i16)) else {
        return Ok(Datum::Null);
    };
    let Some(idx) = ctx.env.snapshot().index(oid) else {
        return Ok(Datum::Null);
    };
    match idx.keys.iter().position(|key| key.column == Some(attnum)) {
        Some(pos) => Ok(Datum::Int4((pos + 1) as i32)),
        None => Ok(Datum::Null),
    }
}
